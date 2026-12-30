//! HTTP/3 WebTransport framing. The native endpoints use draft-17. Browser
//! CONNECT negotiation also recognizes the draft-02 and draft-07 signals.

mod capsules;
mod connect;
mod protocol;
pub mod qpack;
mod streams;
#[cfg(test)]
mod tests;

pub use capsules::{WebTransportCapsules, WebTransportClose};
pub use connect::{
    WebTransportConnectRequest, WebTransportConnectResponse, valid_authority, valid_origin,
    valid_path,
};
pub use streams::{
    WebTransportDatagram, WebTransportStreamHeader, WebTransportStreamKind, decode_wt_datagram,
    encode_wt_datagram, write_wt_bi_header, write_wt_uni_header,
};

use std::collections::HashSet;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FramedWireCodec, StructSchema, WireDecode, WireEncode,
    WireFrame, WireInspect, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{QUIC_VARINT_MAX, QuicVarInt, read_varint_u64_cursor, write_varint_u64},
    webtransport::qpack::{HeaderField, decode_field_section, encode_qpack_headers},
};

/// Unidirectional HTTP/3 stream types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum H3UniStreamType {
    Control,
    Push,
    QpackEncoder,
    QpackDecoder,
    WebTransport,
    Unknown(u64),
}

impl H3UniStreamType {
    pub const ID_CONTROL: u64 = 0x00;
    pub const ID_PUSH: u64 = 0x01;
    pub const ID_QPACK_ENCODER: u64 = 0x02;
    pub const ID_QPACK_DECODER: u64 = 0x03;
    pub const ID_WEBTRANSPORT_UNI: u64 = 0x54;

    pub const fn from_wire(v: u64) -> Self {
        match v {
            Self::ID_CONTROL => Self::Control,
            Self::ID_PUSH => Self::Push,
            Self::ID_QPACK_ENCODER => Self::QpackEncoder,
            Self::ID_QPACK_DECODER => Self::QpackDecoder,
            Self::ID_WEBTRANSPORT_UNI => Self::WebTransport,
            other => Self::Unknown(other),
        }
    }

    pub const fn to_wire(self) -> u64 {
        match self {
            Self::Control => Self::ID_CONTROL,
            Self::Push => Self::ID_PUSH,
            Self::QpackEncoder => Self::ID_QPACK_ENCODER,
            Self::QpackDecoder => Self::ID_QPACK_DECODER,
            Self::WebTransport => Self::ID_WEBTRANSPORT_UNI,
            Self::Unknown(v) => v,
        }
    }
}

/// Signal value prefixing bidirectional WebTransport streams (`0x41`).
pub const H3_FRAME_WEBTRANSPORT_BI_STREAM: u64 = 0x41;

/// The HTTP/3 WebTransport wire version is independent of the negotiated MOQT version.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WebTransportVersion {
    Draft02,
    Draft07,
    Draft17,
}

// draft-ietf-webtrans-http3-02 §8.2 and -07 §8.2. The server accepts one
// session and RFC 9297 DATAGRAM, even on these browser CONNECT profiles.
pub const H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02: u64 = 0x2b60_3742;
pub const H3_SETTING_WT_MAX_SESSIONS_DRAFT07: u64 = 0xc671_706a;

/// Normative HTTP/3 `SETTINGS` identifiers used for WebTransport negotiation.
pub const H3_SETTING_QPACK_MAX_TABLE_CAPACITY: u64 = 0x01;
pub const H3_SETTING_MAX_FIELD_SECTION_SIZE: u64 = 0x06;
pub const H3_SETTING_QPACK_BLOCKED_STREAMS: u64 = 0x07;
pub const H3_SETTING_ENABLE_CONNECT_PROTOCOL: u64 = 0x08;
pub const H3_SETTING_H3_DATAGRAM: u64 = 0x33;
// draft-ietf-webtrans-http3-17 §9.2. YAMS dedicates the connection to
// one session and does not enable optional session-level flow control (§5.1).
pub const H3_SETTING_WT_ENABLED: u64 = 0x20b8_933b;
pub const H3_SETTING_WT_INITIAL_MAX_STREAMS_UNI: u64 = 0x2b64;
pub const H3_SETTING_WT_INITIAL_MAX_STREAMS_BIDI: u64 = 0x2b65;
pub const H3_SETTING_WT_INITIAL_MAX_DATA: u64 = 0x2b61;

/// RFC 9114 §4.2.2 uncompressed field section limit, including QPACK overhead.
pub const MAX_FIELD_SECTION_SIZE: u64 = 16 * 1024;
const MAX_SETTINGS: usize = 256;

/// Protocol error codes used by the single-session WebTransport endpoint.
pub mod error_code {
    // RFC 9114 §8.1.
    pub const H3_NO_ERROR: u64 = 0x0100;
    pub const H3_STREAM_CREATION_ERROR: u64 = 0x0103;
    pub const H3_CLOSED_CRITICAL_STREAM: u64 = 0x0104;
    pub const H3_FRAME_UNEXPECTED: u64 = 0x0105;
    pub const H3_FRAME_ERROR: u64 = 0x0106;
    pub const H3_EXCESSIVE_LOAD: u64 = 0x0107;
    pub const H3_ID_ERROR: u64 = 0x0108;
    pub const H3_SETTINGS_ERROR: u64 = 0x0109;
    pub const H3_MISSING_SETTINGS: u64 = 0x010a;
    pub const H3_REQUEST_REJECTED: u64 = 0x010b;
    pub const H3_REQUEST_INCOMPLETE: u64 = 0x010d;
    pub const H3_MESSAGE_ERROR: u64 = 0x010e;
    // draft-ietf-webtrans-http3-17 §9.5.
    pub const WT_BUFFERED_STREAM_REJECTED: u64 = 0x3994_bd84;
    pub const WT_SESSION_GONE: u64 = 0x170d_7b68;
    pub const WT_FLOW_CONTROL_ERROR: u64 = 0x045d_4487;
    pub const WT_ALPN_ERROR: u64 = 0x0817_b3dd;
    pub const WT_REQUIREMENTS_NOT_MET: u64 = 0x212c_0d48;
}

fn framing(reason: &'static str) -> MoqFormatError {
    MoqFormatError::WebTransportFraming(reason.to_owned())
}

/// draft-ietf-webtrans-http3-17 §§4.4, 9.5. Keep the reserved HTTP/3
/// error code after each block of 30 WebTransport application errors free.
const WT_APPLICATION_ERROR_FIRST: u64 = 0x52e4_a40f_a8db;
const WT_APPLICATION_ERROR_LAST: u64 = 0x52e5_ac98_3162;
const H3_RESERVED_STRIDE: u64 = 0x1f;
const H3_RESERVED_FIRST: u64 = 0x21;

pub const fn wt_stream_error_to_h3(code: u32) -> u64 {
    let code = code as u64;
    WT_APPLICATION_ERROR_FIRST + code + code / (H3_RESERVED_STRIDE - 1)
}

/// None means a reset without a WebTransport application error.
pub const fn h3_stream_error_to_wt(code: u64) -> Option<u32> {
    if code < WT_APPLICATION_ERROR_FIRST
        || code > WT_APPLICATION_ERROR_LAST
        || (code - H3_RESERVED_FIRST).is_multiple_of(H3_RESERVED_STRIDE)
    {
        return None;
    }
    let shifted = code - WT_APPLICATION_ERROR_FIRST;
    Some((shifted - shifted / H3_RESERVED_STRIDE) as u32)
}

// Include the WebTransport draft assignments as well as the registry.
// The open-ended reserved progression 0x1f * N + 0x21 is shown through
// 0x4d. Higher gaps are left unmapped, including any further reserved IDs.
wire_codec::value_table! {
    H3FrameType, "http3.frame_type", media_standards::IANA_HTTP3_PARAMETERS, None,
    [
        (Exact(H3Frame::TYPE_DATA), Assigned, "DATA", "Carries HTTP message content."),
        (Exact(H3Frame::TYPE_HEADERS), Assigned, "HEADERS", "Carries a QPACK field section."),
        (Exact(0x02), Reserved, "Reserved", "HTTP/2 PRIORITY is prohibited in HTTP/3."),
        (Exact(H3Frame::TYPE_CANCEL_PUSH), Assigned, "CANCEL_PUSH", "Cancels a server push by Push ID."),
        (Exact(H3Frame::TYPE_SETTINGS), Assigned, "SETTINGS", "Advertises connection settings."),
        (Exact(H3Frame::TYPE_PUSH_PROMISE), Assigned, "PUSH_PROMISE", "Promises a pushed request and its Push ID."),
        (Exact(0x06), Reserved, "Reserved", "HTTP/2 PING is prohibited in HTTP/3."),
        (Exact(H3Frame::TYPE_GOAWAY), Assigned, "GOAWAY", "Indicates the first request or push that will not be accepted."),
        (Range(0x08, 0x09), Reserved, "Reserved", "HTTP/2 WINDOW_UPDATE and CONTINUATION are prohibited in HTTP/3."),
        (Range(0x0a, 0x0b), Unassigned, "Unassigned", "No registered frame type."),
        (Exact(0x0c), Assigned, "ORIGIN", "Advertises origins for which a connection can be used."),
        (Exact(H3Frame::TYPE_MAX_PUSH_ID), Assigned, "MAX_PUSH_ID", "Sets the highest Push ID the server may promise."),
        (Range(0x0e, H3_RESERVED_FIRST - 1), Unassigned, "Unassigned", "No registered frame type."),
        (Exact(H3_RESERVED_FIRST), Reserved, "Reserved", "Reserved to exercise handling of unknown frame types."),
        (Range(H3_RESERVED_FIRST + 1, H3_RESERVED_FIRST + H3_RESERVED_STRIDE - 1), Unassigned, "Unassigned", "No registered frame type."),
        (Exact(H3_RESERVED_FIRST + H3_RESERVED_STRIDE), Reserved, "Reserved", "Reserved to exercise handling of unknown frame types."),
        (Exact(H3_FRAME_WEBTRANSPORT_BI_STREAM), Reserved, "WT_STREAM", "WebTransport bidirectional stream signal with no frame length."),
        (Range(H3_FRAME_WEBTRANSPORT_BI_STREAM + 1, 0x4c), Unassigned, "Unassigned", "No registered frame type."),
        (Exact(0x4d), Assigned, "METADATA", "Provisional HTTP metadata frame."),
        (Exact(0xf0700), Assigned, "PRIORITY_UPDATE", "Updates the priority of a request stream."),
        (Exact(0xf0701), Assigned, "PRIORITY_UPDATE", "Updates the priority of a push stream."),
    ]
}

wire_codec::value_table! {
    H3Setting, "http3.setting_id", media_standards::IANA_HTTP3_PARAMETERS, None,
    [
        (Exact(0x00), Reserved, "Reserved", "Reserved HTTP/3 setting identifier."),
        (Exact(H3_SETTING_QPACK_MAX_TABLE_CAPACITY), Assigned, "SETTINGS_QPACK_MAX_TABLE_CAPACITY", "Maximum QPACK dynamic table capacity in bytes."),
        (Range(0x02, 0x05), Reserved, "Reserved", "HTTP/2 setting identifiers prohibited in HTTP/3."),
        (Exact(H3_SETTING_MAX_FIELD_SECTION_SIZE), Assigned, "SETTINGS_MAX_FIELD_SECTION_SIZE", "Maximum uncompressed field section size in bytes."),
        (Exact(H3_SETTING_QPACK_BLOCKED_STREAMS), Assigned, "SETTINGS_QPACK_BLOCKED_STREAMS", "Maximum number of streams blocked on QPACK inserts."),
        (Exact(H3_SETTING_ENABLE_CONNECT_PROTOCOL), Assigned, "SETTINGS_ENABLE_CONNECT_PROTOCOL", "A value of one enables Extended CONNECT."),
        (Exact(H3_RESERVED_FIRST), Reserved, "Reserved", "Reserved to exercise handling of unknown settings."),
        (Exact(H3_SETTING_H3_DATAGRAM), Assigned, "SETTINGS_H3_DATAGRAM", "A value of one enables HTTP Datagrams."),
        (Exact(H3_RESERVED_FIRST + H3_RESERVED_STRIDE), Reserved, "Reserved", "Reserved to exercise handling of unknown settings."),
        (Exact(H3_SETTING_WT_INITIAL_MAX_DATA), Assigned, "SETTINGS_WT_INITIAL_MAX_DATA", "Initial byte limit for a WebTransport session."),
        (Exact(H3_SETTING_WT_INITIAL_MAX_STREAMS_UNI), Assigned, "SETTINGS_WT_INITIAL_MAX_STREAMS_UNI", "Initial unidirectional stream limit per WebTransport session."),
        (Exact(H3_SETTING_WT_INITIAL_MAX_STREAMS_BIDI), Assigned, "SETTINGS_WT_INITIAL_MAX_STREAMS_BIDI", "Initial bidirectional stream limit per WebTransport session."),
        (Exact(0x4d44), Assigned, "SETTINGS_ENABLE_METADATA", "Provisional metadata capability."),
        (Exact(H3_SETTING_WT_ENABLED), Assigned, "SETTINGS_WT_ENABLED", "A value of one advertises WebTransport draft-17 support."),
        (Exact(H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02), Assigned, "SETTINGS_ENABLE_WEBTRANSPORT", "A value of one advertises the draft-02 WebTransport profile."),
        (Exact(H3_SETTING_WT_MAX_SESSIONS_DRAFT07), Assigned, "SETTINGS_WEBTRANSPORT_MAX_SESSIONS", "Maximum number of concurrent WebTransport sessions in draft-07."),
    ]
}

/// Strongly-typed HTTP/3 Control / Request stream frame.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "h3_frame", spec = media_standards::RFC9114, syntax = "7.1")]
#[wire_transient(
    frame_type,
    values = H3FrameType,
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_17, clause = "9.3", role = value_table),
    doc = "HTTP/3 frame type. Values of the form 0x1f * N + 0x21 are reserved."
)]
#[wire_transient(
    frame_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Byte length of frame_payload as a QUIC variable-length integer."
)]
#[wire_transient(
    frame_payload,
    domain = Contextual,
    doc = "Frame-type-specific payload (DATA bytes, QPACK HEADERS block, SETTINGS pairs, or GOAWAY ID)."
)]
#[wire_transient(
    setting_id,
    values = H3Setting,
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_17, clause = "9.2", role = value_table),
    syntax = "7.2.4",
    constraint = "7.2.4.1",
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_17, clause = "3.1", role = semantics),
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_07, clause = "8.2", role = value_table),
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_02, clause = "8.2", role = value_table),
    doc = "HTTP/3 SETTINGS identifier varint (including WebTransport capability settings).",
    note = "HTTP/2 identifiers 0x02 through 0x05 and values of the form 0x1f * N + 0x21 are reserved."
)]
#[wire_transient(
    setting_val,
    domain = Contextual,
    syntax = "7.2.4",
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_17, clause = "3.1", role = semantics),
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_07, clause = "8.2", role = value_table),
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_02, clause = "8.2", role = value_table),
    doc = "The setting_id selects a boolean capability, a numeric limit or an extension-specific value."
)]
#[wire_transient(
    goaway_id,
    domain = Identifier,
    syntax = "7.2.6",
    doc = "Stream ID (server-to-client) or Push ID (client-to-server) in a GOAWAY frame."
)]
pub enum H3Frame {
    Data(Bytes),
    Headers(Vec<HeaderField>),
    Settings(Vec<(u64, u64)>),
    Goaway(u64),
    Unknown { frame_type: u64, payload: Bytes },
}

impl std::fmt::Debug for H3Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Data(data) => f.debug_struct("Data").field("len", &data.len()).finish(),
            Self::Headers(headers) => f
                .debug_struct("Headers")
                .field("count", &headers.len())
                .finish(),
            Self::Settings(settings) => f.debug_tuple("Settings").field(settings).finish(),
            Self::Goaway(id) => f.debug_tuple("Goaway").field(id).finish(),
            Self::Unknown {
                frame_type,
                payload,
            } => f
                .debug_struct("Unknown")
                .field("frame_type", frame_type)
                .field("len", &payload.len())
                .finish(),
        }
    }
}

impl H3Frame {
    pub const TYPE_DATA: u64 = 0x00;
    pub const TYPE_HEADERS: u64 = 0x01;
    pub const TYPE_CANCEL_PUSH: u64 = 0x03;
    pub const TYPE_SETTINGS: u64 = 0x04;
    pub const TYPE_PUSH_PROMISE: u64 = 0x05;
    pub const TYPE_GOAWAY: u64 = 0x07;
    pub const TYPE_MAX_PUSH_ID: u64 = 0x0d;

    /// HTTP/2 frame types that are forbidden in HTTP/3 (RFC 9114 §7.2.8).
    pub const fn is_reserved_type(id: u64) -> bool {
        matches!(id, 0x02 | 0x06 | 0x08 | 0x09)
    }

    /// One session per connection. A server cannot offer draft-17 to a
    /// peer that did not negotiate QUIC reliable reset (draft-17 §3.1).
    pub fn encode_server_control_stream_init(reset_stream_at: bool) -> Bytes {
        let mut extensions = vec![
            (H3_SETTING_ENABLE_CONNECT_PROTOCOL, 1),
            (H3_SETTING_H3_DATAGRAM, 1),
            (H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02, 1),
            (H3_SETTING_WT_MAX_SESSIONS_DRAFT07, 1),
        ];
        if reset_stream_at {
            extensions.push((H3_SETTING_WT_ENABLED, 1));
        }
        Self::control_stream(&extensions)
    }

    pub fn encode_client_control_stream_init() -> Bytes {
        Self::control_stream(&[(H3_SETTING_H3_DATAGRAM, 1), (H3_SETTING_WT_ENABLED, 1)])
    }

    /// A plain HTTP/3 connection advertises no WebTransport capability.
    pub fn encode_http3_control_stream_init() -> Bytes {
        Self::control_stream(&[])
    }

    fn control_stream(extensions: &[(u64, u64)]) -> Bytes {
        let mut buf = BytesMut::with_capacity(32);
        let mut writer = ByteWriter::new(&mut buf);
        write_varint_u64(&mut writer, H3UniStreamType::ID_CONTROL).unwrap();
        let mut settings = vec![
            (H3_SETTING_QPACK_MAX_TABLE_CAPACITY, 0),
            (H3_SETTING_MAX_FIELD_SECTION_SIZE, MAX_FIELD_SECTION_SIZE),
            (H3_SETTING_QPACK_BLOCKED_STREAMS, 0),
        ];
        settings.extend_from_slice(extensions);
        Self::Settings(settings).encode(&mut writer).unwrap();
        buf.freeze()
    }

    /// Consume only the DATA header. CONNECT can carry a capsule across
    /// several DATA frames, or a whole capsule before the DATA frame ends.
    pub fn take_data_header(buf: &mut BytesMut) -> Option<u64> {
        let (ty, len, header_len) = peek_header(buf)?;
        if ty != Self::TYPE_DATA {
            return None;
        }
        buf.advance(header_len);
        Some(len)
    }

    /// Bound the declared length before the framed decoder reserves a buffer.
    pub fn try_decode_bounded(buf: &mut BytesMut, limit: usize) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::with_max_frame_len(limit).decode_frame(buf)
    }

    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode_frame(buf)
    }
}

impl WireEncode for H3Frame {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Data(b) => {
                write_varint_u64(writer, Self::TYPE_DATA)?;
                write_varint_u64(writer, b.len() as u64)?;
                writer.write_slice(b);
            }
            Self::Headers(fields) => {
                let mut qpack_block = BytesMut::with_capacity(64);
                encode_qpack_headers(fields, &mut ByteWriter::new(&mut qpack_block));
                write_varint_u64(writer, Self::TYPE_HEADERS)?;
                write_varint_u64(writer, qpack_block.len() as u64)?;
                writer.write_slice(&qpack_block);
            }
            Self::Settings(pairs) => {
                let mut payload_len = 0usize;
                for &(k, v) in pairs {
                    if k > QUIC_VARINT_MAX {
                        return Err(MoqFormatError::VarIntOverflow(k));
                    }
                    if v > QUIC_VARINT_MAX {
                        return Err(MoqFormatError::VarIntOverflow(v));
                    }
                    payload_len += QuicVarInt::encoded_len(k) + QuicVarInt::encoded_len(v);
                }
                write_varint_u64(writer, Self::TYPE_SETTINGS)?;
                write_varint_u64(writer, payload_len as u64)?;
                for &(k, v) in pairs {
                    write_varint_u64(writer, k)?;
                    write_varint_u64(writer, v)?;
                }
            }
            Self::Goaway(id) => {
                if *id > QUIC_VARINT_MAX {
                    return Err(MoqFormatError::VarIntOverflow(*id));
                }
                let len = QuicVarInt::encoded_len(*id) as u64;
                write_varint_u64(writer, Self::TYPE_GOAWAY)?;
                write_varint_u64(writer, len)?;
                write_varint_u64(writer, *id)?;
            }
            Self::Unknown {
                frame_type,
                payload,
            } => {
                write_varint_u64(writer, *frame_type)?;
                write_varint_u64(writer, payload.len() as u64)?;
                writer.write_slice(payload);
            }
        }
        Ok(())
    }
}

impl WireInspect for H3Frame {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let frame_type = read_varint_u64_cursor(cursor, f.frame_type, "h3.frame_type")?;
        let frame_len = cursor.try_map_quic_varint(f.frame_length, |n| {
            usize::try_from(n).map_err(|_| framing("HTTP/3 frame length overflow"))
        })?;
        cursor
            .sub_bytes(f.frame_payload, frame_len, |payload| match frame_type {
                Self::TYPE_DATA => Ok(Self::Data(payload.remaining_bytes(f.frame_payload))),
                Self::TYPE_HEADERS => decode_field_section(payload).map(Self::Headers),
                Self::TYPE_SETTINGS => {
                    let mut settings = Vec::new();
                    let mut seen = HashSet::new();
                    while payload.has_remaining() {
                        if settings.len() == MAX_SETTINGS {
                            return Err(framing("too many HTTP/3 settings"));
                        }
                        let k = payload.try_map_quic_varint(f.setting_id, |id| {
                            if matches!(id, 0x02..=0x05) {
                                return Err(framing("reserved HTTP/2 setting in HTTP/3 SETTINGS"));
                            }
                            if !seen.insert(id) {
                                return Err(framing("duplicate HTTP/3 setting"));
                            }
                            Ok(id)
                        })?;
                        let v = payload.try_map_quic_varint(f.setting_val, |value| {
                            if matches!(
                                k,
                                H3_SETTING_ENABLE_CONNECT_PROTOCOL
                                    | H3_SETTING_H3_DATAGRAM
                                    | H3_SETTING_WT_ENABLED
                                    | H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02
                            ) && value > 1
                            {
                                return Err(framing("invalid boolean HTTP/3 setting"));
                            }
                            Ok(value)
                        })?;
                        settings.push((k, v));
                    }
                    Ok(Self::Settings(settings))
                }
                Self::TYPE_GOAWAY => {
                    let id = read_varint_u64_cursor(payload, f.goaway_id, "h3.goaway.id")?;
                    if payload.has_remaining() {
                        return Err(framing("trailing bytes in GOAWAY"));
                    }
                    Ok(Self::Goaway(id))
                }
                other => Ok(Self::Unknown {
                    frame_type: other,
                    payload: payload.remaining_bytes(f.frame_payload),
                }),
            })
            .map_err(|e| e.at_field("h3.frame_payload"))
    }
}

impl WireDecode for H3Frame {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

// RFC 9114 §7.1 and RFC 9297 §3.2 share the same type/length delimiter.
fn peek_header(buf: &[u8]) -> Option<(u64, u64, usize)> {
    let mut peek = ByteReader::from_slice(buf);
    let ty = peek.try_read_quic_varint()?;
    let len = peek.try_read_quic_varint()?;
    Some((ty, len, buf.len() - peek.remaining()))
}

impl WireFrame for H3Frame {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        let Some((_, frame_len, header_len)) = peek_header(buf) else {
            return Ok(None);
        };
        let len = usize::try_from(frame_len)
            .ok()
            .and_then(|len| len.checked_add(header_len))
            .ok_or_else(|| framing("HTTP/3 frame length overflow"))?;
        Ok(Some(len))
    }
}
