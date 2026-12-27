//! Allowlisted, fixed-size CLI records. WireTap events may carry credentials,
//! free text, key material and entire packets. Never move those to the writer.

use client_utils::tap::{
    ManifestKind, TapDir, TapEvent, TapHandshakeEvent as Handshake, TapQosEvent as Qos,
    TapSignalingEvent as Signal, TapTransportKind as Transport,
};
use serde::Serialize;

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
        direction: Direction,
        stream_id: u64,
        bytes: usize,
    },
    MsfCatalog {
        bytes: usize,
    },
    TransportUnit {
        id: u64,
        direction: Direction,
        bytes: usize,
        #[serde(flatten)]
        packet: PacketSummary,
    },
    SequenceGap {
        track_key: u64,
        expected_seq: u64,
        actual_seq: u64,
    },
    Feedback {
        direction: Direction,
    },
    RtxRecovered {
        media_ssrc: u32,
        rtx_seq: u16,
        recovered_seq: u16,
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
    MoqObject {
        track_alias: u64,
        group_id: u64,
        subgroup_id: Option<u64>,
        object_id: u64,
        status: u8,
    },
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
                } => Self::MoqtControl {
                    direction: direction.into(),
                    stream_id,
                    bytes: raw_bytes.len(),
                },
                Signal::MsfCatalog { raw_json, .. } => Self::MsfCatalog {
                    bytes: raw_json.len(),
                },
            },
            TapEvent::TransportUnit {
                id,
                direction,
                kind,
                payload,
            } => Self::TransportUnit {
                id: id.0,
                direction: direction.into(),
                bytes: payload.len(),
                packet: kind.into(),
            },
            TapEvent::Qos(qos) => match qos {
                Qos::SequenceGap {
                    track_key,
                    expected_seq,
                    actual_seq,
                } => Self::SequenceGap {
                    track_key,
                    expected_seq,
                    actual_seq,
                },
                Qos::Feedback { direction, .. } => Self::Feedback {
                    direction: direction.into(),
                },
                Qos::RtxRecovered {
                    media_ssrc,
                    rtx_seq,
                    recovered_seq,
                } => Self::RtxRecovered {
                    media_ssrc,
                    rtx_seq,
                    recovered_seq,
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

impl From<Transport> for PacketSummary {
    fn from(kind: Transport) -> Self {
        match kind {
            Transport::FlvTag {
                tag_type,
                timestamp_ms,
                stream_id,
            } => Self::FlvTag {
                tag_type,
                timestamp_ms,
                stream_id,
            },
            Transport::MpegTsPacket {
                pid,
                continuity_counter,
                discontinuity,
                ..
            } => Self::MpegTsPacket {
                pid,
                continuity_counter,
                discontinuity,
            },
            Transport::RtmpChunk {
                csid,
                msid,
                msg_type_id,
                ..
            } => Self::RtmpChunk {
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
            } => Self::Rtp {
                ssrc,
                payload_type,
                seq,
                timestamp,
                marker,
                is_rtx,
            },
            Transport::Rtcp { .. } => Self::Rtcp,
            Transport::MoqObject {
                track_alias,
                group_id,
                subgroup_id,
                object_id,
                status,
                ..
            } => Self::MoqObject {
                track_alias,
                group_id,
                subgroup_id,
                object_id,
                status,
            },
            Transport::TurnData { channel_number, .. } => Self::TurnData { channel_number },
            Transport::IsobmffBox { .. } => Self::IsobmffBox,
            Transport::SrtPacket {
                is_control,
                seq_or_type,
                timestamp_us,
                dst_socket_id,
            } => Self::SrtPacket {
                is_control,
                seq_or_type,
                timestamp_us,
                dst_socket_id,
            },
            Transport::RistGre { protocol_type, .. } => Self::RistGre { protocol_type },
            Transport::Sctp { .. } => Self::Sctp,
            Transport::WebSocketFrame { opcode, fin } => Self::WebSocketFrame { opcode, fin },
        }
    }
}
