//! Allowlisted, bounded CLI records. WireTap events may carry credentials,
//! free text, key material and entire packets. Never move those to the writer.

use client_utils::tap::{
    ManifestKind, TapDeliveryStep, TapDir, TapEvent, TapFrameSource,
    TapHandshakeEvent as Handshake, TapMoqDelivery, TapQosEvent as Qos, TapRtpAdmission,
    TapRtpParameter, TapRtpSource, TapRtpVideoRecord, TapRtxSkip, TapSignalingEvent as Signal,
    TapTransportKind as Transport,
};
use moq_formats::transport::{
    messages::{ControlStreamMessage, RequestStreamMessage},
    params::MessageParameter,
};
use stream_types::tap_archive::{
    DeliveryStep, Direction, MAX_UNIT_IDS, MoqCatalog, MoqControl, MoqDelivery, MoqDirection,
    MoqMessage, MoqObject, PacketSummary, RtpAdmission, RtpSource, RtxSkip, TapSummary as Summary,
    UnitStatus,
};
use wire_codec::WireDecode;

fn packet_direction(dir: TapDir) -> Direction {
    match dir {
        TapDir::Tx => Direction::Tx,
        TapDir::Rx => Direction::Rx,
    }
}

fn moq_direction(dir: TapDir) -> MoqDirection {
    match dir {
        TapDir::Tx => MoqDirection::Tx,
        TapDir::Rx => MoqDirection::Rx,
    }
}

fn rtp_source(source: TapRtpSource) -> RtpSource {
    RtpSource {
        unit: source.unit.0,
        track_key: source.track_key,
        media_ssrc: source.media_ssrc,
        generation: source.generation.map(|unit| unit.0),
    }
}

// Only retain the producer's list. A table identity, a trigger packet or a
// negotiated parameter is not an extra contribution to the media frame.
fn unit_status(
    count: usize,
    missing_fragments: u16,
    source: Option<&TapFrameSource>,
) -> UnitStatus {
    if count == 0 {
        return UnitStatus::Unknown;
    }
    if count > MAX_UNIT_IDS {
        return UnitStatus::BudgetExceeded;
    }
    let incomplete = match source {
        Some(TapFrameSource::RtpVideo(video)) => {
            video.omitted
                || matches!(
                    video.record,
                    TapRtpVideoRecord::Picture {
                        incomplete: true,
                        ..
                    }
                )
                || video.parameters.iter().any(|(_, origin)| match origin {
                    TapRtpParameter::Negotiated => false,
                    TapRtpParameter::Packets { incomplete, .. } => *incomplete,
                    TapRtpParameter::BeforeGap
                    | TapRtpParameter::NotCaptured
                    | TapRtpParameter::NoUniquePacket => true,
                })
        }
        Some(TapFrameSource::MpegTsVideo(video)) => video.missing_packets != 0,
        Some(TapFrameSource::MpegTsVvc(video)) => video.packet_seqs.len() != count,
        Some(TapFrameSource::MpegTsVvcConfig { .. } | TapFrameSource::IsoBmff(_)) | None => false,
    };
    if incomplete || missing_fragments != 0 {
        UnitStatus::Partial
    } else {
        UnitStatus::Recorded
    }
}

fn request_label(request: &RequestStreamMessage) -> MoqMessage {
    match request {
        RequestStreamMessage::Subscribe(_) => MoqMessage::Subscribe,
        RequestStreamMessage::SubscribeOk(_) => MoqMessage::SubscribeOk,
        RequestStreamMessage::PublishNamespace(_) => MoqMessage::PublishNamespace,
        RequestStreamMessage::SubscribeNamespace(_) => MoqMessage::SubscribeNamespace,
        RequestStreamMessage::SubscribeTracks(_) => MoqMessage::SubscribeTracks,
        RequestStreamMessage::Namespace(_) => MoqMessage::Namespace,
        RequestStreamMessage::NamespaceDone(_) => MoqMessage::NamespaceDone,
        RequestStreamMessage::PublishSkipped(_) => MoqMessage::PublishSkipped,
        RequestStreamMessage::Publish(_) => MoqMessage::Publish,
        RequestStreamMessage::PublishDone(_) => MoqMessage::PublishDone,
        RequestStreamMessage::PublishStateNotify(_) => MoqMessage::PublishStateNotify,
        RequestStreamMessage::Fetch(_) => MoqMessage::Fetch,
        RequestStreamMessage::TrackStatus(_) => MoqMessage::TrackStatus,
        RequestStreamMessage::RequestUpdate(_) => MoqMessage::RequestUpdate,
        RequestStreamMessage::RequestOk(_) => MoqMessage::RequestOk,
        RequestStreamMessage::RequestError(_) => MoqMessage::RequestError,
        RequestStreamMessage::Goaway(_) => MoqMessage::Goaway,
    }
}

pub(super) fn manifest(kind: ManifestKind, bytes: usize) -> Summary {
    match kind {
        ManifestKind::HlsPlaylist => Summary::HlsPlaylist { bytes },
        ManifestKind::DashMpd => Summary::DashMpd { bytes },
    }
}

pub(super) fn summarize(event: TapEvent) -> Summary {
    match event {
        TapEvent::Handshake(handshake) => match handshake {
            Handshake::TcpConnected { duration, .. } => Summary::TcpConnected {
                duration_ms: duration.as_millis() as u64,
            },
            Handshake::TlsEstablished { peer_certs_der, .. } => Summary::TlsEstablished {
                certificates: peer_certs_der.len(),
            },
            Handshake::StunTransaction {
                direction,
                raw,
                is_retransmit,
                ..
            } => Summary::StunTransaction {
                direction: packet_direction(direction),
                bytes: raw.len(),
                is_retransmit,
            },
            Handshake::TurnLifecycle { .. } => Summary::TurnLifecycle,
            Handshake::RtmpHandshake { direction, raw, .. } => Summary::RtmpHandshake {
                direction: packet_direction(direction),
                bytes: raw.len(),
            },
            Handshake::IcePairCheck {
                direction,
                nominated,
                ..
            } => Summary::IcePairCheck {
                direction: packet_direction(direction),
                nominated,
            },
            Handshake::DtlsEstablished { peer_cert_len, .. } => {
                Summary::DtlsEstablished { peer_cert_len }
            }
            Handshake::QuicEstablished { .. } => Summary::QuicEstablished,
            Handshake::SrtEstablished {
                socket_id,
                peer_socket_id,
                latency_ms,
                encrypted,
                ..
            } => Summary::SrtEstablished {
                socket_id,
                peer_socket_id,
                latency_ms,
                encrypted,
            },
        },
        TapEvent::Signaling(signal) => match signal {
            Signal::SipControl {
                direction,
                status_code,
                bytes,
            } => Summary::SipControl {
                direction: packet_direction(direction),
                status_code,
                bytes,
            },
            Signal::HttpRawHead {
                direction,
                status_code,
                raw_head,
            } => Summary::HttpRawHead {
                direction: packet_direction(direction),
                status_code,
                bytes: raw_head.len(),
            },
            Signal::Sdp {
                direction,
                sdp_text,
                ..
            } => Summary::Sdp {
                direction: packet_direction(direction),
                bytes: sdp_text.len(),
            },
            Signal::RtspControl {
                direction,
                raw_bytes,
                ..
            } => Summary::RtspControl {
                direction: packet_direction(direction),
                bytes: raw_bytes.len(),
            },
            Signal::RtmpAmfCommand {
                direction,
                csid,
                msid,
                raw_payload,
                ..
            } => Summary::RtmpAmfCommand {
                direction: packet_direction(direction),
                csid,
                msid,
                bytes: raw_payload.len(),
            },
            Signal::MoqtControl {
                direction,
                stream_id,
                raw_bytes,
                ..
            } => {
                // Only parser-owned names may enter the capture. A tap can supply an
                // arbitrary label, and malformed frames must never leak raw bytes.
                let wire_bytes = raw_bytes.len();
                let request = RequestStreamMessage::decode_exact(raw_bytes.clone()).ok();
                let message = request.as_ref().map(request_label).or_else(|| {
                    ControlStreamMessage::decode_exact(raw_bytes).ok().map(
                        |control| match control {
                            ControlStreamMessage::Setup(_) => MoqMessage::Setup,
                            ControlStreamMessage::Goaway(_) => MoqMessage::Goaway,
                        },
                    )
                });
                Summary::MoqtControl {
                    moq: MoqControl {
                        direction: moq_direction(direction),
                        stream_id,
                        message,
                        wire_bytes,
                        request_id: request.as_ref().and_then(|m| m.request_id()).map(|id| id.0),
                        fill: request.as_ref().is_some_and(|m| {
                            m.parameters()
                                .iter()
                                .any(|p| matches!(p, MessageParameter::FillParameters(_)))
                        }),
                    },
                }
            }
            Signal::MsfCatalog {
                direction,
                raw_json,
                ..
            } => Summary::MsfCatalog {
                moq: MoqCatalog {
                    direction: moq_direction(direction),
                    snapshot_bytes: raw_json.len(),
                },
            },
        },
        TapEvent::TransportUnit {
            id,
            direction,
            kind,
            payload,
        } => transport(id.0, direction, kind, payload.len()),
        TapEvent::Qos(qos) => match qos {
            Qos::SequenceGap {
                source,
                expected_seq,
                actual_seq,
            } => Summary::SequenceGap {
                source: rtp_source(source),
                expected_seq,
                actual_seq,
            },
            Qos::Feedback { direction, .. } => Summary::Feedback {
                direction: packet_direction(direction),
            },
            Qos::RtpAdmission {
                source,
                seq,
                decision,
            } => Summary::RtpAdmission {
                source: rtp_source(source),
                seq,
                decision: match decision {
                    TapRtpAdmission::Accepted => RtpAdmission::Accepted,
                    TapRtpAdmission::Resynchronized => RtpAdmission::Resynchronized,
                    TapRtpAdmission::AlreadyBuffered => RtpAdmission::AlreadyBuffered,
                    TapRtpAdmission::BehindWindow => RtpAdmission::BehindWindow,
                    TapRtpAdmission::RetiredSource => RtpAdmission::RetiredSource,
                    TapRtpAdmission::AuxiliaryRejected => RtpAdmission::AuxiliaryRejected,
                    TapRtpAdmission::UnexpectedPayloadType => RtpAdmission::UnexpectedPayloadType,
                    TapRtpAdmission::IngestFailed => RtpAdmission::IngestFailed,
                },
            },
            Qos::RtxRecovered {
                source,
                rtx_ssrc,
                rtx_seq,
                recovered_seq,
                repaired_gap,
            } => Summary::RtxRecovered {
                source: rtp_source(source),
                rtx_ssrc,
                rtx_seq,
                recovered_seq,
                repaired_gap,
            },
            Qos::RtxSkipped {
                source,
                rtx_ssrc,
                rtx_seq,
                reason,
            } => Summary::RtxSkipped {
                source: rtp_source(source),
                rtx_ssrc,
                rtx_seq,
                reason: match reason {
                    TapRtxSkip::Malformed => RtxSkip::Malformed,
                    TapRtxSkip::PaddingProbe => RtxSkip::PaddingProbe,
                },
            },
            Qos::LiveQueue(decision) => Summary::LiveQueue(decision),
            Qos::FrameDelivery {
                frame_seq,
                submission,
                step,
            } => Summary::FrameDelivery {
                frame_seq,
                submission,
                step: match step {
                    TapDeliveryStep::Offered => DeliveryStep::Offered,
                    TapDeliveryStep::OfferRejected => DeliveryStep::OfferRejected,
                    TapDeliveryStep::SubmitFailed => DeliveryStep::SubmitFailed,
                    TapDeliveryStep::Submitted => DeliveryStep::Submitted,
                    TapDeliveryStep::Flushed => DeliveryStep::Flushed,
                    TapDeliveryStep::FlushFailed => DeliveryStep::FlushFailed,
                    TapDeliveryStep::FlushTimedOut => DeliveryStep::FlushTimedOut,
                    TapDeliveryStep::FlushCancelled => DeliveryStep::FlushCancelled,
                },
            },
            Qos::FrameLineage {
                frame_seq,
                units,
                missing_fragments,
                is_keyframe,
                source,
            } => Summary::FrameLineage {
                frame_seq,
                units: units.len(),
                unit_status: unit_status(units.len(), missing_fragments, source.as_ref()),
                unit_ids: units.iter().take(MAX_UNIT_IDS).map(|unit| unit.0).collect(),
                missing_fragments,
                is_keyframe,
            },
        },
    }
}

fn transport(id: u64, direction: TapDir, kind: Transport, bytes: usize) -> Summary {
    let packet = match kind {
        Transport::FlvTag {
            tag_type,
            timestamp_ms,
            stream_id,
        } => PacketSummary::FlvTag {
            tag_type,
            timestamp_ms,
            stream_id,
        },
        Transport::MpegTsPacket {
            pid,
            continuity_counter,
            discontinuity,
            ..
        } => PacketSummary::MpegTsPacket {
            pid,
            continuity_counter,
            discontinuity,
        },
        Transport::RtmpChunk {
            csid,
            msid,
            msg_type_id,
            ..
        } => PacketSummary::RtmpChunk {
            csid,
            msid,
            msg_type_id,
        },
        Transport::Rtp {
            ssrc,
            payload_type,
            seq,
            timestamp,
            marker,
            is_rtx,
            ..
        } => PacketSummary::Rtp {
            ssrc,
            payload_type,
            seq,
            timestamp,
            marker,
            is_rtx,
        },
        Transport::Rtcp { .. } => PacketSummary::Rtcp,
        Transport::MoqObject {
            request_id,
            delivery,
            group_id,
            object_id,
            status,
            loc_header,
        } => {
            let (route, track_alias, subscription_id) = match delivery {
                TapMoqDelivery::Subgroup { track_alias, .. } => {
                    (MoqDelivery::Subgroup, Some(track_alias), None)
                }
                TapMoqDelivery::Datagram { track_alias } => {
                    (MoqDelivery::Datagram, Some(track_alias), None)
                }
                TapMoqDelivery::Fetch { .. } => (MoqDelivery::Fetch, None, None),
                TapMoqDelivery::Fill {
                    subscription_id, ..
                } => (MoqDelivery::Fill, None, Some(subscription_id)),
            };
            return Summary::MoqObject {
                moq: MoqObject {
                    direction: moq_direction(direction),
                    unit_id: id,
                    delivery: route,
                    subscription_id,
                    request_id,
                    track_alias,
                    group_id,
                    subgroup_id: delivery.subgroup_id(),
                    object_id,
                    status,
                    property_bytes: loc_header.len(),
                    payload_bytes: bytes,
                },
            };
        }
        Transport::TurnData { channel_number, .. } => PacketSummary::TurnData { channel_number },
        Transport::IsobmffBox { .. } => PacketSummary::IsobmffBox,
        Transport::SrtPacket {
            is_control,
            seq_or_type,
            timestamp_us,
            dst_socket_id,
        } => PacketSummary::SrtPacket {
            is_control,
            seq_or_type,
            timestamp_us,
            dst_socket_id,
        },
        Transport::RistGre { protocol_type, .. } => PacketSummary::RistGre { protocol_type },
        Transport::Sctp { .. } => PacketSummary::Sctp,
        Transport::WebSocketFrame { opcode, fin } => PacketSummary::WebSocketFrame { opcode, fin },
    };
    Summary::TransportUnit {
        id,
        direction: packet_direction(direction),
        bytes,
        packet,
    }
}
