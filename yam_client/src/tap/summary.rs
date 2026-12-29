//! Allowlisted, fixed-size CLI records. WireTap events may carry credentials,
//! free text, key material and entire packets. Never move those to the writer.

use client_utils::tap::{
    ManifestKind, TapDeliveryStep, TapDir, TapEvent, TapHandshakeEvent as Handshake,
    TapMoqDelivery, TapQosEvent as Qos, TapRtpAdmission, TapRtpSource, TapRtxSkip,
    TapSignalingEvent as Signal, TapTransportKind as Transport,
};
use moq_formats::transport::{
    messages::{ControlStreamMessage, RequestStreamMessage},
    params::MessageParameter,
};
use serde::Serialize;
use wire_codec::WireDecode;

#[derive(Debug, Clone, Copy, Serialize)]
pub(super) enum Direction {
    Tx,
    Rx,
}

impl From<TapDir> for Direction {
    fn from(dir: TapDir) -> Self {
        match dir {
            TapDir::Tx => Self::Tx,
            TapDir::Rx => Self::Rx,
        }
    }
}

fn moq_direction(direction: TapDir) -> &'static str {
    match direction {
        TapDir::Tx => "tx",
        TapDir::Rx => "rx",
    }
}

#[derive(Debug, Copy, Clone, Serialize)]
pub(super) struct MoqControl {
    direction: &'static str,
    stream_id: u64,
    message: Option<&'static str>,
    wire_bytes: usize,
    request_id: Option<u64>,
    fill: bool,
}

#[derive(Debug, Copy, Clone, Serialize)]
pub(super) struct MoqCatalog {
    direction: &'static str,
    snapshot_bytes: usize,
}

#[derive(Debug, Copy, Clone, Serialize)]
pub(super) struct MoqObject {
    direction: &'static str,
    unit_id: u64,
    delivery: &'static str,
    subscription_id: Option<u64>,
    request_id: u64,
    track_alias: Option<u64>,
    group_id: u64,
    subgroup_id: Option<u64>,
    object_id: u64,
    status: u8,
    property_bytes: usize,
    payload_bytes: usize,
}

#[derive(Debug, Copy, Clone, Serialize)]
pub(super) struct RtpSource {
    unit: u64,
    track_key: u64,
    media_ssrc: Option<u32>,
    generation: Option<u64>,
}

impl From<TapRtpSource> for RtpSource {
    fn from(source: TapRtpSource) -> Self {
        Self {
            unit: source.unit.0,
            track_key: source.track_key,
            media_ssrc: source.media_ssrc,
            generation: source.generation.map(|unit| unit.0),
        }
    }
}

#[derive(Debug, Copy, Clone, Serialize)]
#[serde(tag = "event")]
pub(super) enum Summary {
    TcpConnected {
        duration_ms: u64,
    },
    TlsEstablished {
        certificates: usize,
    },
    StunTransaction {
        direction: Direction,
        bytes: usize,
        is_retransmit: bool,
    },
    TurnLifecycle,
    RtmpHandshake {
        direction: Direction,
        bytes: usize,
    },
    IcePairCheck {
        direction: Direction,
        nominated: bool,
    },
    DtlsEstablished {
        peer_cert_len: Option<usize>,
    },
    QuicEstablished,
    SrtEstablished {
        socket_id: u32,
        peer_socket_id: u32,
        latency_ms: u16,
        encrypted: bool,
    },
    SipControl {
        direction: Direction,
        status_code: Option<u16>,
        bytes: usize,
    },
    HttpRawHead {
        direction: Direction,
        status_code: Option<u16>,
        bytes: usize,
    },
    Sdp {
        direction: Direction,
        bytes: usize,
    },
    RtspControl {
        direction: Direction,
        bytes: usize,
    },
    RtmpAmfCommand {
        direction: Direction,
        csid: u32,
        msid: u32,
        bytes: usize,
    },
    MoqtControl {
        moq: MoqControl,
    },
    MsfCatalog {
        moq: MoqCatalog,
    },
    MoqObject {
        moq: MoqObject,
    },
    TransportUnit {
        id: u64,
        direction: Direction,
        bytes: usize,
        #[serde(flatten)]
        packet: PacketSummary,
    },
    SequenceGap {
        #[serde(flatten)]
        source: RtpSource,
        expected_seq: u16,
        actual_seq: u16,
    },
    Feedback {
        direction: Direction,
    },
    RtpAdmission {
        #[serde(flatten)]
        source: RtpSource,
        seq: u16,
        decision: &'static str,
    },
    RtxRecovered {
        #[serde(flatten)]
        source: RtpSource,
        rtx_ssrc: u32,
        rtx_seq: u16,
        recovered_seq: u16,
        repaired_gap: bool,
    },
    RtxSkipped {
        #[serde(flatten)]
        source: RtpSource,
        rtx_ssrc: u32,
        rtx_seq: u16,
        reason: &'static str,
    },
    LiveQueue(media_core::delivery::LiveQueueDecision),
    FrameDelivery {
        frame_seq: u64,
        submission: Option<u64>,
        step: &'static str,
    },
    FrameLineage {
        frame_seq: u64,
        units: usize,
        missing_fragments: u16,
        is_keyframe: bool,
    },
    HlsPlaylist {
        bytes: usize,
    },
    DashMpd {
        bytes: usize,
    },
}

#[derive(Debug, Copy, Clone, Serialize)]
#[serde(tag = "kind")]
pub(super) enum PacketSummary {
    FlvTag {
        tag_type: u8,
        timestamp_ms: u32,
        stream_id: u32,
    },
    MpegTsPacket {
        pid: u16,
        continuity_counter: u8,
        discontinuity: bool,
    },
    RtmpChunk {
        csid: u32,
        msid: u32,
        msg_type_id: u8,
    },
    Rtp {
        ssrc: u32,
        payload_type: u8,
        seq: u16,
        timestamp: u32,
        marker: bool,
        is_rtx: bool,
    },
    Rtcp,
    TurnData {
        channel_number: Option<u16>,
    },
    IsobmffBox,
    SrtPacket {
        is_control: bool,
        seq_or_type: u32,
        timestamp_us: u32,
        dst_socket_id: u32,
    },
    RistGre {
        protocol_type: u16,
    },
    Sctp,
    WebSocketFrame {
        opcode: u8,
        fin: bool,
    },
}

impl Summary {
    pub(super) fn manifest(kind: ManifestKind, bytes: usize) -> Self {
        match kind {
            ManifestKind::HlsPlaylist => Self::HlsPlaylist { bytes },
            ManifestKind::DashMpd => Self::DashMpd { bytes },
        }
    }
}

impl From<TapEvent> for Summary {
    fn from(event: TapEvent) -> Self {
        match event {
            TapEvent::Handshake(handshake) => match handshake {
                Handshake::TcpConnected { duration, .. } => Self::TcpConnected {
                    duration_ms: duration.as_millis() as u64,
                },
                Handshake::TlsEstablished { peer_certs_der, .. } => Self::TlsEstablished {
                    certificates: peer_certs_der.len(),
                },
                Handshake::StunTransaction {
                    direction,
                    raw,
                    is_retransmit,
                    ..
                } => Self::StunTransaction {
                    direction: direction.into(),
                    bytes: raw.len(),
                    is_retransmit,
                },
                Handshake::TurnLifecycle { .. } => Self::TurnLifecycle,
                Handshake::RtmpHandshake { direction, raw, .. } => Self::RtmpHandshake {
                    direction: direction.into(),
                    bytes: raw.len(),
                },
                Handshake::IcePairCheck {
                    direction,
                    nominated,
                    ..
                } => Self::IcePairCheck {
                    direction: direction.into(),
                    nominated,
                },
                Handshake::DtlsEstablished { peer_cert_len, .. } => {
                    Self::DtlsEstablished { peer_cert_len }
                }
                Handshake::QuicEstablished { .. } => Self::QuicEstablished,
                Handshake::SrtEstablished {
                    socket_id,
                    peer_socket_id,
                    latency_ms,
                    encrypted,
                    ..
                } => Self::SrtEstablished {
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
                } => Self::SipControl {
                    direction: direction.into(),
                    status_code,
                    bytes,
                },
                Signal::HttpRawHead {
                    direction,
                    status_code,
                    raw_head,
                } => Self::HttpRawHead {
                    direction: direction.into(),
                    status_code,
                    bytes: raw_head.len(),
                },
                Signal::Sdp {
                    direction,
                    sdp_text,
                    ..
                } => Self::Sdp {
                    direction: direction.into(),
                    bytes: sdp_text.len(),
                },
                Signal::RtspControl {
                    direction,
                    raw_bytes,
                    ..
                } => Self::RtspControl {
                    direction: direction.into(),
                    bytes: raw_bytes.len(),
                },
                Signal::RtmpAmfCommand {
                    direction,
                    csid,
                    msid,
                    raw_payload,
                    ..
                } => Self::RtmpAmfCommand {
                    direction: direction.into(),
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
                    let message = request
                        .as_ref()
                        .map(RequestStreamMessage::message_name)
                        .or_else(|| {
                            ControlStreamMessage::decode_exact(raw_bytes)
                                .ok()
                                .map(|c| c.message_name())
                        });
                    Self::MoqtControl {
                        moq: MoqControl {
                            direction: moq_direction(direction),
                            stream_id,
                            message,
                            wire_bytes,
                            request_id: request
                                .as_ref()
                                .and_then(|m| m.request_id())
                                .map(|id| id.0),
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
                } => Self::MsfCatalog {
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
            } => Self::transport(id.0, direction, kind, payload.len()),
            TapEvent::Qos(qos) => match qos {
                Qos::SequenceGap {
                    source,
                    expected_seq,
                    actual_seq,
                } => Self::SequenceGap {
                    source: source.into(),
                    expected_seq,
                    actual_seq,
                },
                Qos::Feedback { direction, .. } => Self::Feedback {
                    direction: direction.into(),
                },
                Qos::RtpAdmission {
                    source,
                    seq,
                    decision,
                } => Self::RtpAdmission {
                    source: source.into(),
                    seq,
                    decision: match decision {
                        TapRtpAdmission::Accepted => "accepted",
                        TapRtpAdmission::Resynchronized => "resynchronized",
                        TapRtpAdmission::AlreadyBuffered => "already_buffered",
                        TapRtpAdmission::BehindWindow => "behind_window",
                        TapRtpAdmission::RetiredSource => "retired_source",
                        TapRtpAdmission::AuxiliaryRejected => "auxiliary_rejected",
                        TapRtpAdmission::UnexpectedPayloadType => "unexpected_payload_type",
                        TapRtpAdmission::IngestFailed => "ingest_failed",
                    },
                },
                Qos::RtxRecovered {
                    source,
                    rtx_ssrc,
                    rtx_seq,
                    recovered_seq,
                    repaired_gap,
                } => Self::RtxRecovered {
                    source: source.into(),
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
                } => Self::RtxSkipped {
                    source: source.into(),
                    rtx_ssrc,
                    rtx_seq,
                    reason: match reason {
                        TapRtxSkip::Malformed => "malformed",
                        TapRtxSkip::PaddingProbe => "padding_probe",
                    },
                },
                Qos::LiveQueue(decision) => Self::LiveQueue(decision),
                Qos::FrameDelivery {
                    frame_seq,
                    submission,
                    step,
                } => Self::FrameDelivery {
                    frame_seq,
                    submission,
                    step: match step {
                        TapDeliveryStep::Offered => "offered",
                        TapDeliveryStep::OfferRejected => "offer_rejected",
                        TapDeliveryStep::SubmitFailed => "submit_failed",
                        TapDeliveryStep::Submitted => "submitted",
                        TapDeliveryStep::Flushed => "flushed",
                        TapDeliveryStep::FlushFailed => "flush_failed",
                        TapDeliveryStep::FlushTimedOut => "flush_timed_out",
                        TapDeliveryStep::FlushCancelled => "flush_cancelled",
                    },
                },
                Qos::FrameLineage {
                    frame_seq,
                    units,
                    missing_fragments,
                    is_keyframe,
                    ..
                } => Self::FrameLineage {
                    frame_seq,
                    units: units.len(),
                    missing_fragments,
                    is_keyframe,
                },
            },
        }
    }
}

impl Summary {
    fn transport(id: u64, direction: TapDir, kind: Transport, bytes: usize) -> Self {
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
                        ("subgroup", Some(track_alias), None)
                    }
                    TapMoqDelivery::Datagram { track_alias } => {
                        ("datagram", Some(track_alias), None)
                    }
                    TapMoqDelivery::Fetch { .. } => ("fetch", None, None),
                    TapMoqDelivery::Fill {
                        subscription_id, ..
                    } => ("fill", None, Some(subscription_id)),
                };
                return Self::MoqObject {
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
            Transport::TurnData { channel_number, .. } => {
                PacketSummary::TurnData { channel_number }
            }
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
            Transport::WebSocketFrame { opcode, fin } => {
                PacketSummary::WebSocketFrame { opcode, fin }
            }
        };
        Self::TransportUnit {
            id,
            direction: direction.into(),
            bytes,
            packet,
        }
    }
}
