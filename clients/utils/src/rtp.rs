//! Receive-side RTP evidence shared by RTSP and WHEP. The transport window
//! owns admission. The payload reader owns access-unit membership.
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use rtp_adapter::{
    engine::{
        RtpAdmission, RtpIngestFrame, RtpIngestOutput, RtpIngestTrackEngine, RtpParameterRecord,
        RtpParameterTrace,
    },
    errors::RtpAdapterResult,
    sdp::{RtpMapSource, RtpPayloadSource},
};
use rtp_formats::{
    packet::{
        RtpTrivialPacket,
        sequencer::{PacketOrigins, ParameterOrigin, ReorderDecision},
    },
    payload_types::RtpCodec,
};

use crate::tap::{
    TapEvent, TapFrameSource, TapQosEvent, TapRtpAdmission, TapRtpCodec, TapRtpMapSource,
    TapRtpNegotiationId, TapRtpParameter, TapRtpPayload, TapRtpRtx, TapRtpSource,
    TapRtpTrackConfig, TapRtpVideoRecord, TapRtpVideoSource, TapUnitId, WireTap,
};

/// A tap can outlive an engine, including a complete reconnect using the same
/// track keys. Allocate once per remote description, never per packet. If the
/// process exhausts its IDs, leave the evidence unbound instead of wrapping.
pub fn new_rtp_negotiation<T: WireTap>() -> Option<TapRtpNegotiationId> {
    if !T::ENABLED {
        return None;
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .ok()
        .map(TapRtpNegotiationId)
}

/// Preserve the exact positions retained by the SDP selection, including
/// implicit profile mappings for which no rtpmap attribute exists.
pub fn tap_rtp_payload(payload_type: u8, source: RtpPayloadSource) -> TapRtpPayload {
    TapRtpPayload {
        payload_type,
        format_index: source.format_index,
        rtpmap: match source.rtpmap {
            RtpMapSource::Attribute(index) => TapRtpMapSource::Attribute(index),
            RtpMapSource::Static => TapRtpMapSource::Static,
        },
        fmtp_index: source.fmtp_index,
    }
}

/// Media sequence identity of a single observed input. The original wire
/// unit is absent for repairs that require more than one datagram.
#[derive(Clone, Copy, Debug)]
pub struct RtpInput {
    pub unit: Option<TapUnitId>,
    pub ssrc: u32,
    pub seq: u16,
}

impl RtpInput {
    /// Keep the input identity on the packet while it waits for ordering
    /// and on the receipt while a compound datagram awaits commit.
    pub fn tag(unit: Option<TapUnitId>, packet: &mut RtpTrivialPacket) -> Self {
        packet.header.origins = unit
            .map(|id| PacketOrigins::single(id.0))
            .unwrap_or_else(PacketOrigins::unmapped);
        Self {
            unit,
            ssrc: packet.header.ssrc,
            seq: packet.header.sequence_number,
        }
    }

    /// An FEC reconstruction can precede the first primary. Its triggering
    /// datagram identifies this receive operation only, never the NAL bytes.
    pub fn recovered_by(trigger: TapUnitId, packet: &mut RtpTrivialPacket) -> Self {
        packet.header.origins = PacketOrigins::recovered_by(trigger.0);
        Self {
            unit: None,
            ssrc: packet.header.ssrc,
            seq: packet.header.sequence_number,
        }
    }
}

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
    negotiation: Option<TapRtpNegotiationId>,
    window: Option<Window>,
}

impl RtpReceiveTap {
    pub fn new(track_key: u64) -> Self {
        Self {
            track_key,
            negotiation: None,
            window: None,
        }
    }

    /// Bind after the client has installed the receiver, before its first
    /// packet. The receiver owns the normalized mapping and initial config.
    #[must_use]
    pub fn configured(
        &mut self,
        negotiation: TapRtpNegotiationId,
        media_index: usize,
        primary: RtpPayloadSource,
        rtx: Option<TapRtpRtx>,
        ingest: &RtpIngestTrackEngine,
    ) -> TapEvent {
        let (codec, map) = ingest.primary_mapping();
        self.negotiation = Some(negotiation);
        TapEvent::Qos(TapQosEvent::RtpTrackConfigured(TapRtpTrackConfig {
            negotiation,
            track_key: self.track_key,
            media_index,
            primary: tap_rtp_payload(map.payload_type, primary),
            codec: match codec {
                RtpCodec::Video(video) => TapRtpCodec::Video(video.as_sdp_name()),
                RtpCodec::Audio(audio) => TapRtpCodec::Audio(audio.as_sdp_name()),
            },
            // The adapter has validated the clock and channel ranges.
            clock_rate: map.clock_rate as u32,
            channels: map.encoding_params.map(|channels| channels as u8),
            initial_config: ingest.has_pending_initial_config(),
            rtx,
        }))
    }

    pub fn source(&self, unit: TapUnitId, media_ssrc: Option<u32>) -> TapRtpSource {
        TapRtpSource {
            unit,
            negotiation: self.negotiation,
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
        self.push_with(now, unit, packet, tap, |packet| {
            ingest.push_rtp(now, packet)
        })
    }

    /// Auxiliary packets participate in the existing reorder window but
    /// cannot establish a replacement source.
    #[inline]
    pub fn push_repair<T: WireTap>(
        &mut self,
        now: Instant,
        unit: Option<TapUnitId>,
        packet: RtpTrivialPacket,
        ingest: &mut RtpIngestTrackEngine,
        tap: &mut T,
    ) -> RtpAdapterResult<RtpIngestOutput> {
        self.push_with(now, unit, packet, tap, |packet| {
            ingest.push_repair(now, packet)
        })
    }

    #[inline]
    fn push_with<T: WireTap>(
        &mut self,
        now: Instant,
        unit: Option<TapUnitId>,
        mut packet: RtpTrivialPacket,
        tap: &mut T,
        push: impl FnOnce(RtpTrivialPacket) -> RtpAdapterResult<RtpIngestOutput>,
    ) -> RtpAdapterResult<RtpIngestOutput> {
        let input = T::ENABLED.then(|| RtpInput::tag(unit, &mut packet));
        let result = push(packet);
        if let Some(input) = input {
            self.observe_admission(
                now,
                input,
                result.as_ref().ok().and_then(|out| out.admission),
                tap,
                |_, _| {},
            );
        }
        result
    }

    /// Report only the committed admission of a compound input. A rejected
    /// source change must not advance the current high-water mark. Report
    /// RTX decapsulation with the committed source before its admission.
    #[inline]
    pub fn observe_admission<T: WireTap>(
        &mut self,
        now: Instant,
        input: RtpInput,
        admission: Option<RtpAdmission>,
        tap: &mut T,
        before_admission_event: impl FnOnce(&mut T, TapRtpSource),
    ) {
        if !T::ENABLED {
            return;
        }
        let RtpInput { unit, ssrc, seq } = input;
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
            return;
        };
        let decision = match admission {
            Some(RtpAdmission::Reorder { decision, .. }) => match decision {
                ReorderDecision::Accepted => TapRtpAdmission::Accepted,
                ReorderDecision::Resynchronized => TapRtpAdmission::Resynchronized,
                ReorderDecision::AlreadyBuffered => TapRtpAdmission::AlreadyBuffered,
                ReorderDecision::BehindWindow => TapRtpAdmission::BehindWindow,
            },
            Some(RtpAdmission::RetiredSource) => TapRtpAdmission::RetiredSource,
            Some(RtpAdmission::AuxiliaryRejected) => TapRtpAdmission::AuxiliaryRejected,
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
    }
}

fn parameter_source(trace: &RtpParameterTrace, media: &PacketOrigins) -> TapRtpVideoSource {
    let (record, inputs) = match &trace.record {
        RtpParameterRecord::Negotiated => (TapRtpVideoRecord::Negotiated, None),
        RtpParameterRecord::Configuration(inputs) => {
            (TapRtpVideoRecord::Configuration, Some(inputs))
        }
        RtpParameterRecord::Picture {
            inserted_prefix,
            nals,
        } => (
            TapRtpVideoRecord::Picture {
                inserted_prefix: *inserted_prefix,
                incomplete: media.units().is_empty(),
            },
            Some(nals),
        ),
    };
    let origin = |input: &ParameterOrigin| match input {
        ParameterOrigin::Negotiated => TapRtpParameter::Negotiated,
        ParameterOrigin::Unavailable => TapRtpParameter::NotCaptured,
        ParameterOrigin::Packets { epoch, .. } if *epoch != trace.scope.epoch => {
            TapRtpParameter::BeforeGap
        }
        ParameterOrigin::Packets { packets, .. } if packets.known_units().is_empty() => {
            TapRtpParameter::NoUniquePacket
        }
        ParameterOrigin::Packets {
            packet_nal,
            packets,
            ..
        } => TapRtpParameter::Packets {
            packet_nal: *packet_nal,
            units: packets
                .known_units()
                .iter()
                .copied()
                .map(TapUnitId)
                .collect(),
            incomplete: packets.units().is_empty(),
        },
    };
    let mut source = TapRtpVideoSource {
        table: TapUnitId(trace.scope.table),
        epoch: trace.scope.epoch,
        revision: trace.scope.revision,
        binding: trace.binding,
        commits: trace.commits.clone(),
        selected_after: trace.changes.selected_after(),
        changes: trace
            .changes
            .entries()
            .iter()
            .map(|change| change.map_source(origin))
            .collect(),
        record,
        parameters: Vec::new(),
        omitted: trace.changes.omitted(),
    };
    if let Some(inputs) = inputs {
        source.omitted |= inputs.omitted()
            || (record == TapRtpVideoRecord::Configuration && inputs.entries().is_empty());
        source.parameters = inputs
            .entries()
            .iter()
            .map(|(ordinal, input)| (*ordinal, origin(input)))
            .collect();
    }
    source
}

/// No lookup by timestamp or sequence number. Unknown contributors are
/// distinct from confirmed loss and never mark a decoded frame as corrupt.
#[inline]
pub fn frame_lineage<T: WireTap>(now: Instant, frame_seq: u64, item: &RtpIngestFrame, tap: &mut T) {
    if T::ENABLED {
        let source = item
            .parameters
            .as_ref()
            .map(|trace| parameter_source(trace, &item.origins));
        let contributors = if source.is_some() {
            item.origins.known_units()
        } else {
            item.origins.units()
        };
        let media = contributors.iter().copied().map(TapUnitId);
        let units = if let Some(source) = &source
            && !source.parameters.is_empty()
        {
            // A declaration can come from an earlier input even when the
            // first record carrying it is an IRAP. Link each AP only once.
            let mut seen = std::collections::HashSet::new();
            let parameters = source
                .parameters
                .iter()
                .flat_map(|(_, origin)| match origin {
                    TapRtpParameter::Packets { units, .. } => units.as_slice(),
                    _ => &[],
                })
                .copied();
            media
                .chain(parameters)
                .filter(|id| seen.insert(*id))
                .collect()
        } else {
            media.collect()
        };
        tap.on_event(
            now,
            TapEvent::Qos(TapQosEvent::FrameLineage {
                source: source.map(|s| TapFrameSource::RtpVideo(Box::new(s))),
                frame_seq,
                units,
                missing_fragments: 0,
                is_keyframe: item.frame.is_video_key_frame(),
            }),
        );
    }
}
