//! Zero-I/O HTTP/3 Extended CONNECT and WebTransport stream/datagram framing (`draft-ietf-webtrans-http3`).

pub mod qpack;

use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    codec::Decoder,
};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FramedWireCodec, StructSchema, WireDecode, WireEncode,
    WireFrame, WireInspect, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{
        QUIC_VARINT_MAX, QuicVarInt, read_varint_u64, read_varint_u64_cursor, write_varint_u64,
    },
    webtransport::qpack::{HeaderField, decode_qpack_headers, encode_qpack_headers},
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

/// Normative HTTP/3 `SETTINGS` identifiers used for WebTransport negotiation.
pub const H3_SETTING_QPACK_MAX_TABLE_CAPACITY: u64 = 0x01;
pub const H3_SETTING_MAX_FIELD_SECTION_SIZE: u64 = 0x06;
pub const H3_SETTING_QPACK_BLOCKED_STREAMS: u64 = 0x07;
pub const H3_SETTING_ENABLE_CONNECT_PROTOCOL: u64 = 0x08;
pub const H3_SETTING_H3_DATAGRAM: u64 = 0x33;
pub const H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT04: u64 = 0x2b60_3742;
pub const H3_SETTING_WEBTRANSPORT_MAX_SESSIONS: u64 = 0xc671_706a;
pub const H3_SETTING_WT_MAX_SESSIONS_DRAFT14: u64 = 0x14e9_cd29;
pub const H3_SETTING_WT_ENABLED: u64 = 0x2c7c_f000;

/// Strongly-typed HTTP/3 Control / Request stream frame.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "h3_frame", spec = media_standards::RFC9114, syntax = "7.1")]
#[wire_transient(
    frame_type,
    doc = "HTTP/3 frame type varint (DATA 0x00, HEADERS 0x01, SETTINGS 0x04, GOAWAY 0x07)."
)]
#[wire_transient(
    frame_length,
    unit = "bytes",
    doc = "Byte length of frame_payload as a QUIC variable-length integer."
)]
#[wire_transient(
    frame_payload,
    doc = "Frame-type-specific payload (DATA bytes, QPACK HEADERS block, SETTINGS pairs, or GOAWAY ID)."
)]
#[wire_transient(
    setting_id,
    syntax = "7.2.4",
    constraint = "7.2.4.1",
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_17, clause = "3.1", role = semantics),
    doc = "HTTP/3 SETTINGS identifier varint (including WebTransport capability settings).",
    note = "HTTP/2 setting identifiers 0x02 through 0x05 are reserved in HTTP/3."
)]
#[wire_transient(
    setting_val,
    syntax = "7.2.4",
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_17, clause = "3.1", role = semantics),
    doc = "HTTP/3 SETTINGS value varint paired with setting_id."
)]
#[wire_transient(
    goaway_id,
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

impl H3Frame {
    pub const TYPE_DATA: u64 = 0x00;
    pub const TYPE_HEADERS: u64 = 0x01;
    pub const TYPE_SETTINGS: u64 = 0x04;
    pub const TYPE_GOAWAY: u64 = 0x07;

    /// Build the canonical HTTP/3 Control Stream initial bytes (`StreamType(0x00)` + `SETTINGS`)
    /// advertising Extended CONNECT, H3 Datagrams, and WebTransport support.
    pub fn encode_control_stream_init() -> Bytes {
        let mut buf = BytesMut::with_capacity(64);
        let mut writer = ByteWriter::new(&mut buf);
        write_varint_u64(&mut writer, H3UniStreamType::ID_CONTROL).unwrap();
        let settings = Self::Settings(vec![
            (H3_SETTING_QPACK_MAX_TABLE_CAPACITY, 0),
            (H3_SETTING_MAX_FIELD_SECTION_SIZE, 16384),
            (H3_SETTING_QPACK_BLOCKED_STREAMS, 0),
            (H3_SETTING_ENABLE_CONNECT_PROTOCOL, 1),
            (H3_SETTING_H3_DATAGRAM, 1),
            (H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT04, 1),
            (H3_SETTING_WEBTRANSPORT_MAX_SESSIONS, 16),
            (H3_SETTING_WT_MAX_SESSIONS_DRAFT14, 16),
            (H3_SETTING_WT_ENABLED, 1),
        ]);
        settings.encode(&mut writer).unwrap();
        buf.freeze()
    }

    /// Build a standard RFC 9114 HTTP/3 Control Stream init (`StreamType(0x00)` + zero-dynamic-table
    /// `SETTINGS`) without requiring WebTransport extensions.
    pub fn encode_http3_control_stream_init() -> Bytes {
        let mut buf = BytesMut::with_capacity(32);
        let mut writer = ByteWriter::new(&mut buf);
        write_varint_u64(&mut writer, H3UniStreamType::ID_CONTROL).unwrap();
        let settings = Self::Settings(vec![
            (H3_SETTING_QPACK_MAX_TABLE_CAPACITY, 0),
            (H3_SETTING_MAX_FIELD_SECTION_SIZE, 16384),
            (H3_SETTING_QPACK_BLOCKED_STREAMS, 0),
        ]);
        settings.encode(&mut writer).unwrap();
        buf.freeze()
    }

    /// Backwards-compatible alias for [`Self::encode_control_stream_init`].
    #[inline]
    pub fn encode_server_control_stream_init() -> Bytes {
        Self::encode_control_stream_init()
    }

    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode(buf)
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
        let frame_len = read_varint_u64_cursor(cursor, f.frame_length, "h3.frame_length")? as usize;
        cursor
            .sub_bytes(f.frame_payload, frame_len, |payload| match frame_type {
                Self::TYPE_DATA => Ok(Self::Data(payload.remaining_bytes(f.frame_payload))),
                Self::TYPE_HEADERS => {
                    let bytes = payload.remaining_bytes(f.frame_payload);
                    let mut r = ByteReader::new(bytes);
                    let headers = decode_qpack_headers(&mut r)?;
                    Ok(Self::Headers(headers))
                }
                Self::TYPE_SETTINGS => {
                    let mut settings = Vec::new();
                    while payload.has_remaining() {
                        let k = read_varint_u64_cursor(payload, f.setting_id, "h3.settings.id")?;
                        if matches!(k, 0x02..=0x05) {
                            return Err(MoqFormatError::WebTransportFraming(format!(
                                "reserved HTTP/2 setting {k:#x} in HTTP/3 SETTINGS"
                            )));
                        }
                        let v = read_varint_u64_cursor(payload, f.setting_val, "h3.settings.val")?;
                        settings.push((k, v));
                    }
                    Ok(Self::Settings(settings))
                }
                Self::TYPE_GOAWAY => {
                    let id = read_varint_u64_cursor(payload, f.goaway_id, "h3.goaway.id")?;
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

impl WireFrame for H3Frame {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        let mut peek = ByteReader::from_slice(buf);
        if peek.try_read_quic_varint().is_none() {
            return Ok(None);
        }
        let Some(frame_len) = peek.try_read_quic_varint() else {
            return Ok(None);
        };
        let header_len = buf.len() - peek.remaining();
        Ok(Some(header_len + (frame_len as usize)))
    }
}

/// Validated WebTransport Extended CONNECT request parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebTransportConnectRequest {
    pub authority: String,
    pub path: String,
    pub available_protocols: Vec<String>,
}

impl WebTransportConnectRequest {
    pub fn from_headers(headers: &[HeaderField]) -> MoqFormatResult<Self> {
        let mut method = None;
        let mut protocol = None;
        let mut scheme = None;
        let mut authority = None;
        let mut path = None;
        let mut available_protocols = Vec::new();

        for h in headers {
            match h.name.as_str() {
                ":method" => method = Some(h.value.as_str()),
                ":protocol" => protocol = Some(h.value.as_str()),
                ":scheme" => scheme = Some(h.value.as_str()),
                ":authority" => authority = Some(h.value.clone()),
                ":path" => path = Some(h.value.clone()),
                "wt-available-protocols" => {
                    for item in h.value.split(',') {
                        let cleaned = item.trim().trim_matches('"');
                        if !cleaned.is_empty() {
                            available_protocols.push(cleaned.to_owned());
                        }
                    }
                }
                _ => {}
            }
        }

        if method != Some("CONNECT") {
            return Err(MoqFormatError::WebTransportFraming(format!(
                "expected :method = CONNECT, got {method:?}"
            )));
        }
        if !matches!(protocol, Some("webtransport" | "webtransport-h3")) {
            return Err(MoqFormatError::WebTransportFraming(format!(
                "expected :protocol = webtransport, got {protocol:?}"
            )));
        }
        if scheme != Some("https") {
            return Err(MoqFormatError::WebTransportFraming(format!(
                "expected :scheme = https, got {scheme:?}"
            )));
        }

        Ok(Self {
            authority: authority.unwrap_or_default(),
            path: path.unwrap_or_else(|| "/".to_owned()),
            available_protocols,
        })
    }

    /// Encode a client HTTP/3 Extended `CONNECT` (`:protocol = webtransport`) `HEADERS` frame.
    pub fn encode_request(&self) -> MoqFormatResult<Bytes> {
        let path = if self.path.is_empty() {
            "/"
        } else {
            self.path.as_str()
        };
        let mut headers = vec![
            HeaderField::new(":method", "CONNECT"),
            HeaderField::new(":protocol", "webtransport"),
            HeaderField::new(":scheme", "https"),
            HeaderField::new(":authority", self.authority.clone()),
            HeaderField::new(":path", path),
            HeaderField::new("sec-webtransport-http3-draft02", "1"),
        ];
        if !self.available_protocols.is_empty() {
            let formatted = self
                .available_protocols
                .iter()
                .map(|p| format!("\"{p}\""))
                .collect::<Vec<_>>()
                .join(", ");
            headers.push(HeaderField::new("wt-available-protocols", formatted));
        }
        H3Frame::Headers(headers).encode_to_bytes()
    }

    pub fn encode_accept_response(selected_protocol: Option<&str>) -> MoqFormatResult<Bytes> {
        let mut headers = vec![
            HeaderField::new(":status", "200"),
            HeaderField::new("sec-webtransport-http3-draft", "draft02"),
        ];
        if let Some(proto) = selected_protocol {
            headers.push(HeaderField::new("wt-protocol", format!("\"{proto}\"")));
        }
        H3Frame::Headers(headers).encode_to_bytes()
    }
}

/// Parsed server HTTP/3 response headers to a client WebTransport Extended `CONNECT` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebTransportConnectResponse {
    pub status: u16,
    pub selected_protocol: Option<String>,
}

impl WebTransportConnectResponse {
    pub fn from_headers(headers: &[HeaderField]) -> MoqFormatResult<Self> {
        let mut status = None;
        let mut selected_protocol = None;

        for h in headers {
            match h.name.as_str() {
                ":status" => {
                    let code = h.value.parse::<u16>().map_err(|_| {
                        MoqFormatError::WebTransportFraming(format!(
                            "invalid :status header '{}'",
                            h.value
                        ))
                    })?;
                    status = Some(code);
                }
                "wt-protocol" => {
                    let cleaned = h.value.trim().trim_matches('"');
                    if !cleaned.is_empty() {
                        selected_protocol = Some(cleaned.to_owned());
                    }
                }
                _ => {}
            }
        }

        let status = status.ok_or_else(|| {
            MoqFormatError::WebTransportFraming(
                "WebTransport CONNECT response missing :status pseudo-header".to_owned(),
            )
        })?;
        Ok(Self {
            status,
            selected_protocol,
        })
    }
}

/// Write WebTransport unidirectional stream prefix (`0x54` + `session_id`).
pub fn write_wt_uni_header(session_id: u64, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
    write_varint_u64(writer, H3UniStreamType::ID_WEBTRANSPORT_UNI)?;
    write_varint_u64(writer, session_id)
}

/// Write WebTransport bidirectional stream prefix (`0x41` + `session_id`).
pub fn write_wt_bi_header(session_id: u64, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
    write_varint_u64(writer, H3_FRAME_WEBTRANSPORT_BI_STREAM)?;
    write_varint_u64(writer, session_id)
}

/// Prepend RFC 9297 Quarter Stream ID (`session_id / 4`) to an HTTP/3 WebTransport datagram.
pub fn encode_wt_datagram(session_id: u64, payload: &[u8]) -> MoqFormatResult<Bytes> {
    let qid = session_id / 4;
    let mut buf = BytesMut::with_capacity(QuicVarInt::encoded_len(qid) + payload.len());
    let mut writer = ByteWriter::new(&mut buf);
    write_varint_u64(&mut writer, qid)?;
    writer.write_slice(payload);
    Ok(buf.freeze())
}

/// Strip RFC 9297 Quarter Stream ID from an incoming HTTP/3 WebTransport datagram, returning `(session_id, payload)`.
pub fn decode_wt_datagram(dgram: Bytes) -> MoqFormatResult<(u64, Bytes)> {
    let mut reader = ByteReader::from_bytes(dgram);
    let qid = read_varint_u64(&mut reader, "wt_datagram.quarter_stream_id")?;
    Ok((qid * 4, reader.read_remaining_bytes()))
}
